// SPDX-License-Identifier: AGPL-3.0-only
// Included by native_gl.c. All GL resources belong to the presentation
// context. Unit 3 leaves the three plane bindings of the video untouched.
static GLuint layer_program;
static struct texture_tile {
    GLuint id;
    uint16_t width,height,rev;
} textures_ui[MAX_HOLES];

static void layer_reset(void) {
    // The EGL context is about to be destroyed with all its objects.
    layer_program=0;
    memset(textures_ui,0,sizeof textures_ui);
}
static void layer_init(void) {
    const char *fs=
        "#ifdef GL_ES\nprecision mediump float;\n#endif\n"
        "varying vec2 tc;uniform sampler2D tile;"
        "void main(){gl_FragColor=texture2D(tile,tc);}";
    GLuint s=p_glCreateProgram();
    GLint ok=0;
    if(s && compile(s,GL_VERTEX_SHADER,vertex) && compile(s,GL_FRAGMENT_SHADER,fs)) {
        p_glBindAttribLocation(s,0,"pos");p_glBindAttribLocation(s,1,"uv");
        p_glLinkProgram(s);p_glGetProgramiv(s,GL_LINK_STATUS,&ok);
        if(ok){
            p_glUseProgram(s);p_glUniform1i(p_glGetUniformLocation(s,"tile"),3);
            p_glUseProgram(program);
        }
    }
    GLenum err=p_glGetError();
    if(ok && err==GL_NO_ERROR)layer_program=s;
    else if(s)p_glDeleteProgram(s);
}
static bool layer_ready(struct tile_ref ref) {
    if(!layer_program || ref.slot>=MAX_HOLES || !ref.rev)return false;
    struct texture_tile *t=&textures_ui[ref.slot];
    if(t->rev==ref.rev)return true;
    struct tile_image img=tiles_take(ref.slot,ref.rev);
    if(!img.pixels)return false;
    if(!t->id)p_glGenTextures(1,&t->id);
    if(!t->id){free(img.pixels);return false;}
    sampler(3,t->id);
    if(t->width==img.w && t->height==img.h)
        p_glTexSubImage2D(GL_TEXTURE_2D,0,0,0,img.w,img.h,GL_RGBA,GL_UNSIGNED_BYTE,img.pixels);
    else
        p_glTexImage2D(GL_TEXTURE_2D,0,GL_RGBA,img.w,img.h,0,GL_RGBA,GL_UNSIGNED_BYTE,img.pixels);
    free(img.pixels);
    p_glActiveTexture(GL_TEXTURE0);
    if(p_glGetError()!=GL_NO_ERROR){t->width=t->height=t->rev=0;return false;}
    t->width=img.w;t->height=img.h;t->rev=img.rev;
    return true;
}
// Split cached textures and real cutouts. The latter remain accessible
// even if the UI shader or a texture allocation fails.
void gpu_prepare_ui(struct view *v,struct layout *ui) {
    struct layout next={0};
    unsigned holes=0;
    for(unsigned i=0;i<ui->count;i++){
        if(layer_ready(ui->refs[i])){
            next.holes[next.count]=ui->holes[i];
            next.refs[next.count++]=ui->refs[i];
        } else ui->holes[holes++]=ui->holes[i];
    }
    ui->count=(uint8_t)holes;
    struct layout *prev=&v->overlay;
    bool changed=prev->count!=next.count ||
        memcmp(prev->holes,next.holes,next.count*sizeof(next.holes[0]));
    for(unsigned i=0;!changed && i<next.count;i++)
        changed=prev->refs[i].slot!=next.refs[i].slot || prev->refs[i].rev!=next.refs[i].rev;
    if(changed){
        *prev=next;
        v->repaint=true;
    }
}
static void layer_draw(const struct view *v) {
    const struct layout *o=&v->overlay;
    if(!o->count || !layer_program)return;
    p_glViewport(0,0,v->attr.width,v->attr.height);
    p_glUseProgram(layer_program);
    p_glEnable(GL_BLEND);
    p_glBlendFunc(GL_ONE,GL_ONE_MINUS_SRC_ALPHA);
    p_glActiveTexture(GL_TEXTURE0+3);
    for(unsigned i=0;i<o->count;i++) {
        const struct rect *r=&o->holes[i];
        float l=r->x*(2.f/65535.f)-1.f, t=1.f-r->y*(2.f/65535.f);
        float right=l+r->w*(2.f/65535.f),bottom=t-r->h*(2.f/65535.f);
        const GLfloat pts[]={l,t,0,0,l,bottom,0,1,right,t,1,0,right,bottom,1,1};
        p_glBindTexture(GL_TEXTURE_2D,textures_ui[o->refs[i].slot].id);
        p_glVertexAttribPointer(0,2,GL_FLOAT,GL_FALSE,4*sizeof(GLfloat),pts);
        p_glVertexAttribPointer(1,2,GL_FLOAT,GL_FALSE,4*sizeof(GLfloat),pts+2);
        p_glDrawArrays(GL_TRIANGLE_STRIP,0,4);
    }
    p_glDisable(GL_BLEND);
    p_glActiveTexture(GL_TEXTURE0);
    p_glUseProgram(program);
}
