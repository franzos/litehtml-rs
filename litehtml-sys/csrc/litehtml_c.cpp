/*
 * litehtml C API wrapper -- implementation
 *
 * Bridges the C vtable-based interface to the C++ document_container
 * virtual class required by litehtml.
 */

#include "litehtml_c.h"
#include <litehtml.h>
#include <litehtml/render_item.h>
#include <algorithm>
#include <cmath>
#include <cstring>
#include <iterator>
#include <memory>
#include <string>
#include <type_traits>
#include <unordered_set>
#include <utility>
#include <vector>

/* --------------------------------------------------------------------------
 * Static assertions for types passed through opaque C pointers via
 * reinterpret_cast.  If litehtml changes a type's layout in an update,
 * these will fire at compile time instead of silently producing UB.
 * -------------------------------------------------------------------------- */

static_assert(std::is_standard_layout<litehtml::font_description>::value,
    "font_description must be standard layout for safe reinterpret_cast");
static_assert(sizeof(litehtml::font_description) > 0,
    "font_description must not be empty");

static_assert(std::is_standard_layout<litehtml::list_marker>::value,
    "list_marker must be standard layout for safe reinterpret_cast");
static_assert(sizeof(litehtml::list_marker) > 0,
    "list_marker must not be empty");

static_assert(std::is_standard_layout<litehtml::background_layer>::value,
    "background_layer must be standard layout for safe reinterpret_cast");
static_assert(sizeof(litehtml::background_layer) > 0,
    "background_layer must not be empty");

// Gradient types inherit from gradient_base (which contains std::vector),
// so they are not standard layout.  The reinterpret_cast usage is still safe
// because we only do T* -> void* -> T* pointer roundtrips through the opaque
// C handle types -- no layout reinterpretation actually occurs.  We assert
// non-zero size so a litehtml update that empties them will be caught.
static_assert(sizeof(litehtml::background_layer::linear_gradient) > 0,
    "linear_gradient must not be empty");
static_assert(sizeof(litehtml::background_layer::radial_gradient) > 0,
    "radial_gradient must not be empty");
static_assert(sizeof(litehtml::background_layer::conic_gradient) > 0,
    "conic_gradient must not be empty");

/* --------------------------------------------------------------------------
 * Conversion helpers between C structs and litehtml C++ types
 * -------------------------------------------------------------------------- */

static lh_position_t to_c(const litehtml::position& p)
{
    lh_position_t r;
    r.x      = p.x;
    r.y      = p.y;
    r.width  = p.width;
    r.height = p.height;
    return r;
}

static litehtml::position to_cpp(const lh_position_t& p)
{
    return litehtml::position(p.x, p.y, p.width, p.height);
}

static lh_size_t to_c(const litehtml::size& s)
{
    lh_size_t r;
    r.width  = s.width;
    r.height = s.height;
    return r;
}

static litehtml::size to_cpp(const lh_size_t& s)
{
    return litehtml::size(s.width, s.height);
}

static lh_web_color_t to_c(const litehtml::web_color& c)
{
    lh_web_color_t r;
    r.red              = c.red;
    r.green            = c.green;
    r.blue             = c.blue;
    r.alpha            = c.alpha;
    r.is_current_color = c.is_current_color ? 1 : 0;
    return r;
}

static litehtml::web_color to_cpp(const lh_web_color_t& c)
{
    litehtml::web_color r(c.red, c.green, c.blue, c.alpha);
    r.is_current_color = (c.is_current_color != 0);
    return r;
}

static lh_font_metrics_t to_c(const litehtml::font_metrics& m)
{
    lh_font_metrics_t r;
    r.font_size   = m.font_size;
    r.height      = m.height;
    r.ascent      = m.ascent;
    r.descent     = m.descent;
    r.x_height    = m.x_height;
    r.ch_width    = m.ch_width;
    r.draw_spaces = m.draw_spaces ? 1 : 0;
    r.sub_shift   = m.sub_shift;
    r.super_shift = m.super_shift;
    return r;
}

static void from_c(const lh_font_metrics_t& c, litehtml::font_metrics& out)
{
    out.font_size   = c.font_size;
    out.height      = c.height;
    out.ascent      = c.ascent;
    out.descent     = c.descent;
    out.x_height    = c.x_height;
    out.ch_width    = c.ch_width;
    out.draw_spaces = (c.draw_spaces != 0);
    out.sub_shift   = c.sub_shift;
    out.super_shift = c.super_shift;
}

static lh_border_radiuses_t to_c(const litehtml::border_radiuses& br)
{
    lh_border_radiuses_t r;
    r.top_left_x     = br.top_left_x;
    r.top_left_y     = br.top_left_y;
    r.top_right_x    = br.top_right_x;
    r.top_right_y    = br.top_right_y;
    r.bottom_right_x = br.bottom_right_x;
    r.bottom_right_y = br.bottom_right_y;
    r.bottom_left_x  = br.bottom_left_x;
    r.bottom_left_y  = br.bottom_left_y;
    return r;
}

static litehtml::border_radiuses to_cpp(const lh_border_radiuses_t& br)
{
    litehtml::border_radiuses r;
    r.top_left_x     = br.top_left_x;
    r.top_left_y     = br.top_left_y;
    r.top_right_x    = br.top_right_x;
    r.top_right_y    = br.top_right_y;
    r.bottom_right_x = br.bottom_right_x;
    r.bottom_right_y = br.bottom_right_y;
    r.bottom_left_x  = br.bottom_left_x;
    r.bottom_left_y  = br.bottom_left_y;
    return r;
}

static lh_border_t to_c(const litehtml::border& b)
{
    lh_border_t r;
    r.width = b.width;
    r.style = static_cast<int>(b.style);
    r.color = to_c(b.color);
    return r;
}

static lh_borders_t to_c(const litehtml::borders& b)
{
    lh_borders_t r;
    r.left   = to_c(b.left);
    r.top    = to_c(b.top);
    r.right  = to_c(b.right);
    r.bottom = to_c(b.bottom);
    r.radius = to_c(b.radius);
    return r;
}

static lh_media_features_t to_c(const litehtml::media_features& mf)
{
    lh_media_features_t r;
    r.type          = static_cast<int>(mf.type);
    r.width         = mf.width;
    r.height        = mf.height;
    r.device_width  = mf.device_width;
    r.device_height = mf.device_height;
    r.color         = mf.color;
    r.color_index   = mf.color_index;
    r.monochrome    = mf.monochrome;
    r.resolution    = mf.resolution;
    return r;
}

static void from_c(const lh_media_features_t& c, litehtml::media_features& out)
{
    out.type          = static_cast<litehtml::media_type>(c.type);
    out.width         = c.width;
    out.height        = c.height;
    out.device_width  = c.device_width;
    out.device_height = c.device_height;
    out.color         = c.color;
    out.color_index   = c.color_index;
    out.monochrome    = c.monochrome;
    out.resolution    = c.resolution;
}

static lh_point_t to_c(const litehtml::pointF& p)
{
    lh_point_t r;
    r.x = p.x;
    r.y = p.y;
    return r;
}

/* --------------------------------------------------------------------------
 * Internal document wrapper
 * -------------------------------------------------------------------------- */

class CDocumentContainer;

struct lh_document_internal
{
    litehtml::document::ptr  doc;
    CDocumentContainer*      container;
    litehtml::position::vector redraw_boxes;
};

/* --------------------------------------------------------------------------
 * CDocumentContainer -- bridges vtable calls to the C callback table
 * -------------------------------------------------------------------------- */

class CDocumentContainer : public litehtml::document_container
{
public:
    lh_container_vtable_t* vtable;
    void*                  user_data;

    CDocumentContainer(lh_container_vtable_t* vt, void* ud)
        : vtable(vt), user_data(ud) {}

    /* -- create_font -- */
    litehtml::uint_ptr create_font(
        const litehtml::font_description& descr,
        const litehtml::document* doc,
        litehtml::font_metrics* fm) override
    {
        if (!vtable->create_font) return 0;

        litehtml::font_description px_descr = descr;
        auto& thickness = px_descr.decoration_thickness;
        if (!thickness.is_predefined())
        {
            // The font isn't measured yet, so ex and ch are half its size.
            litehtml::font_metrics metrics;
            metrics.font_size = descr.size;
            metrics.x_height = metrics.ch_width = descr.size / 2;
            thickness.set_value(doc->to_pixels(thickness, metrics, descr.size), litehtml::css_units_px);
        }

        auto* fd = reinterpret_cast<const lh_font_description_t*>(&px_descr);
        lh_font_metrics_t c_fm = {};

        litehtml::uint_ptr result = vtable->create_font(user_data, fd, &c_fm);

        if (fm)
            from_c(c_fm, *fm);

        return result;
    }

    /* -- delete_font -- */
    void delete_font(litehtml::uint_ptr hFont) override
    {
        if (vtable->delete_font)
            vtable->delete_font(user_data, hFont);
    }

    /* -- text_width -- */
    litehtml::pixel_t text_width(const char* text, litehtml::uint_ptr hFont) override
    {
        if (!vtable->text_width) return 0;
        return vtable->text_width(user_data, text, hFont);
    }

    /* -- draw_text -- */
    void draw_text(litehtml::uint_ptr hdc,
                   const char* text,
                   litehtml::uint_ptr hFont,
                   litehtml::web_color color,
                   const litehtml::position& pos) override
    {
        if (!vtable->draw_text) return;
        vtable->draw_text(user_data, hdc, text, hFont, to_c(color), to_c(pos));
    }

    /* -- pt_to_px -- */
    litehtml::pixel_t pt_to_px(float pt) const override
    {
        if (!vtable->pt_to_px) return pt;
        return vtable->pt_to_px(user_data, pt);
    }

    /* -- get_default_font_size -- */
    litehtml::pixel_t get_default_font_size() const override
    {
        if (!vtable->get_default_font_size) return 16;
        return vtable->get_default_font_size(user_data);
    }

    /* -- get_default_font_name -- */
    const char* get_default_font_name() const override
    {
        if (!vtable->get_default_font_name) return "serif";
        return vtable->get_default_font_name(user_data);
    }

    /* -- draw_list_marker -- */
    void draw_list_marker(litehtml::uint_ptr hdc,
                          const litehtml::list_marker& marker) override
    {
        if (!vtable->draw_list_marker) return;
        auto* m = reinterpret_cast<const lh_list_marker_t*>(&marker);
        vtable->draw_list_marker(user_data, hdc, m);
    }

    /* -- load_image -- */
    void load_image(const char* src, const char* baseurl,
                    bool redraw_on_ready) override
    {
        if (!vtable->load_image) return;
        vtable->load_image(user_data, src, baseurl, redraw_on_ready ? 1 : 0);
    }

    /* -- get_image_size -- */
    void get_image_size(const char* src, const char* baseurl,
                        litehtml::size& sz) override
    {
        if (!vtable->get_image_size) return;
        lh_size_t c_sz = to_c(sz);
        vtable->get_image_size(user_data, src, baseurl, &c_sz);
        sz.width  = c_sz.width;
        sz.height = c_sz.height;
    }

    /* -- draw_image -- */
    void draw_image(litehtml::uint_ptr hdc,
                    const litehtml::background_layer& layer,
                    const std::string& url,
                    const std::string& base_url) override
    {
        if (!vtable->draw_image) return;
        auto* bl = reinterpret_cast<const lh_background_layer_t*>(&layer);
        vtable->draw_image(user_data, hdc, bl, url.c_str(), base_url.c_str());
    }

    /* -- draw_solid_fill -- */
    void draw_solid_fill(litehtml::uint_ptr hdc,
                         const litehtml::background_layer& layer,
                         const litehtml::web_color& color) override
    {
        if (!vtable->draw_solid_fill) return;
        auto* bl = reinterpret_cast<const lh_background_layer_t*>(&layer);
        vtable->draw_solid_fill(user_data, hdc, bl, to_c(color));
    }

    /* -- draw_linear_gradient -- */
    void draw_linear_gradient(
        litehtml::uint_ptr hdc,
        const litehtml::background_layer& layer,
        const litehtml::background_layer::linear_gradient& gradient) override
    {
        if (!vtable->draw_linear_gradient) return;
        auto* bl = reinterpret_cast<const lh_background_layer_t*>(&layer);
        auto* lg = reinterpret_cast<const lh_linear_gradient_t*>(&gradient);
        vtable->draw_linear_gradient(user_data, hdc, bl, lg);
    }

    /* -- draw_radial_gradient -- */
    void draw_radial_gradient(
        litehtml::uint_ptr hdc,
        const litehtml::background_layer& layer,
        const litehtml::background_layer::radial_gradient& gradient) override
    {
        if (!vtable->draw_radial_gradient) return;
        auto* bl = reinterpret_cast<const lh_background_layer_t*>(&layer);
        auto* rg = reinterpret_cast<const lh_radial_gradient_t*>(&gradient);
        vtable->draw_radial_gradient(user_data, hdc, bl, rg);
    }

    /* -- draw_conic_gradient -- */
    void draw_conic_gradient(
        litehtml::uint_ptr hdc,
        const litehtml::background_layer& layer,
        const litehtml::background_layer::conic_gradient& gradient) override
    {
        if (!vtable->draw_conic_gradient) return;
        auto* bl = reinterpret_cast<const lh_background_layer_t*>(&layer);
        auto* cg = reinterpret_cast<const lh_conic_gradient_t*>(&gradient);
        vtable->draw_conic_gradient(user_data, hdc, bl, cg);
    }

    /* -- draw_borders -- */
    void draw_borders(litehtml::uint_ptr hdc,
                      const litehtml::borders& borders,
                      const litehtml::position& draw_pos,
                      bool root) override
    {
        if (!vtable->draw_borders) return;
        vtable->draw_borders(user_data, hdc,
                             to_c(borders), to_c(draw_pos),
                             root ? 1 : 0);
    }

    /* -- set_caption -- */
    void set_caption(const char* caption) override
    {
        if (vtable->set_caption)
            vtable->set_caption(user_data, caption);
    }

    /* -- set_base_url -- */
    void set_base_url(const char* base_url) override
    {
        if (vtable->set_base_url)
            vtable->set_base_url(user_data, base_url);
    }

    /* -- link -- */
    void link(const std::shared_ptr<litehtml::document>& /*doc*/,
              const litehtml::element::ptr& /*el*/) override
    {
        if (vtable->link)
            vtable->link(user_data);
    }

    /* -- on_anchor_click -- */
    void on_anchor_click(const char* url,
                         const litehtml::element::ptr& /*el*/) override
    {
        if (vtable->on_anchor_click)
            vtable->on_anchor_click(user_data, url);
    }

    /* -- on_mouse_event -- */
    void on_mouse_event(const litehtml::element::ptr& /*el*/,
                        litehtml::mouse_event event) override
    {
        if (vtable->on_mouse_event)
            vtable->on_mouse_event(user_data, static_cast<int>(event));
    }

    /* -- set_cursor -- */
    void set_cursor(const char* cursor) override
    {
        if (vtable->set_cursor)
            vtable->set_cursor(user_data, cursor);
    }

    /* -- transform_text -- */
    void transform_text(litehtml::string& text,
                        litehtml::text_transform tt) override
    {
        if (!vtable->transform_text) return;

        litehtml::string result = text;
        litehtml::string* result_ptr = &result;

        vtable->transform_text(
            user_data,
            text.c_str(),
            static_cast<int>(tt),
            [](void* ctx, const char* r) noexcept {
                auto* p = static_cast<litehtml::string*>(ctx);
                *p = r ? r : "";
            },
            result_ptr);

        text = result;
    }

    /* -- import_css -- */
    void import_css(litehtml::string& text,
                    const litehtml::string& url,
                    litehtml::string& baseurl) override
    {
        if (!vtable->import_css) return;

        litehtml::string result;
        litehtml::string* result_ptr = &result;
        litehtml::string new_baseurl;
        litehtml::string* baseurl_ptr = &new_baseurl;

        auto set_string = [](void* ctx, const char* r) noexcept {
            auto* p = static_cast<litehtml::string*>(ctx);
            *p = r ? r : "";
        };

        vtable->import_css(
            user_data,
            url.c_str(),
            baseurl.c_str(),
            set_string,
            result_ptr,
            set_string,
            baseurl_ptr);

        text = result;
        if (!new_baseurl.empty()) {
            baseurl = new_baseurl;
        }
    }

    /* -- set_clip -- */
    void set_clip(const litehtml::position& pos,
                  const litehtml::border_radiuses& bdr_radius) override
    {
        if (vtable->set_clip)
            vtable->set_clip(user_data, to_c(pos), to_c(bdr_radius));
    }

    /* -- del_clip -- */
    void del_clip() override
    {
        if (vtable->del_clip)
            vtable->del_clip(user_data);
    }

    /* -- get_viewport -- */
    void get_viewport(litehtml::position& viewport) const override
    {
        if (!vtable->get_viewport) return;
        lh_position_t c_vp = to_c(viewport);
        vtable->get_viewport(user_data, &c_vp);
        viewport = to_cpp(c_vp);
    }

    /* -- create_element -- */
    litehtml::element::ptr create_element(
        const char* /*tag_name*/,
        const litehtml::string_map& /*attributes*/,
        const std::shared_ptr<litehtml::document>& /*doc*/) override
    {
        /* Return null so litehtml creates the default element. */
        return nullptr;
    }

    /* -- get_media_features -- */
    void get_media_features(litehtml::media_features& media) const override
    {
        if (!vtable->get_media_features) return;
        lh_media_features_t c_mf = to_c(media);
        vtable->get_media_features(user_data, &c_mf);
        from_c(c_mf, media);
    }

    /* -- get_language -- */
    void get_language(litehtml::string& language,
                      litehtml::string& culture) const override
    {
        if (!vtable->get_language) return;

        struct LangCtx {
            litehtml::string* lang;
            litehtml::string* cult;
        } ctx = {&language, &culture};

        vtable->get_language(
            user_data,
            [](void* c, const char* lang, const char* cult) noexcept {
                auto* lc = static_cast<LangCtx*>(c);
                *lc->lang = lang ? lang : "";
                *lc->cult = cult ? cult : "";
            },
            &ctx);
    }
};

/* --------------------------------------------------------------------------
 * Accessor functions -- font_description
 * -------------------------------------------------------------------------- */

extern "C" {

const char* lh_font_description_family(const lh_font_description_t* fd)
{
    try {
        if (!fd) return "";
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->family.c_str();
    } catch (...) {
        return "";
    }
}

float lh_font_description_size(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0.0f;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->size;
    } catch (...) {
        return 0.0f;
    }
}

int lh_font_description_style(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return static_cast<int>(d->style);
    } catch (...) {
        return 0;
    }
}

int lh_font_description_weight(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->weight;
    } catch (...) {
        return 0;
    }
}

int lh_font_description_decoration_line(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->decoration_line;
    } catch (...) {
        return 0;
    }
}

int lh_font_description_decoration_thickness_is_predefined(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 1;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->decoration_thickness.is_predefined() ? 1 : 0;
    } catch (...) {
        return 1;
    }
}

int lh_font_description_decoration_thickness_predef(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->decoration_thickness.is_predefined() ? d->decoration_thickness.predef() : 0;
    } catch (...) {
        return 0;
    }
}

float lh_font_description_decoration_thickness_value(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0.0f;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->decoration_thickness.is_predefined() ? 0.0f : d->decoration_thickness.val();
    } catch (...) {
        return 0.0f;
    }
}

int lh_font_description_decoration_style(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return static_cast<int>(d->decoration_style);
    } catch (...) {
        return 0;
    }
}

lh_web_color_t lh_font_description_decoration_color(const lh_font_description_t* fd)
{
    try {
        if (!fd) return {};
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return to_c(d->decoration_color);
    } catch (...) {
        return {};
    }
}

const char* lh_font_description_emphasis_style(const lh_font_description_t* fd)
{
    try {
        if (!fd) return "";
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->emphasis_style.c_str();
    } catch (...) {
        return "";
    }
}

lh_web_color_t lh_font_description_emphasis_color(const lh_font_description_t* fd)
{
    try {
        if (!fd) return {};
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return to_c(d->emphasis_color);
    } catch (...) {
        return {};
    }
}

int lh_font_description_emphasis_position(const lh_font_description_t* fd)
{
    try {
        if (!fd) return 0;
        const auto* d = reinterpret_cast<const litehtml::font_description*>(fd);
        return d->emphasis_position;
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Accessor functions -- list_marker
 * -------------------------------------------------------------------------- */

const char* lh_list_marker_image(const lh_list_marker_t* m)
{
    try {
        if (!m) return "";
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return mk->image.c_str();
    } catch (...) {
        return "";
    }
}

const char* lh_list_marker_baseurl(const lh_list_marker_t* m)
{
    try {
        if (!m) return "";
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return mk->baseurl;
    } catch (...) {
        return "";
    }
}

int lh_list_marker_type(const lh_list_marker_t* m)
{
    try {
        if (!m) return 0;
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return static_cast<int>(mk->marker_type);
    } catch (...) {
        return 0;
    }
}

lh_web_color_t lh_list_marker_color(const lh_list_marker_t* m)
{
    try {
        if (!m) return {};
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return to_c(mk->color);
    } catch (...) {
        return {};
    }
}

lh_position_t lh_list_marker_pos(const lh_list_marker_t* m)
{
    try {
        if (!m) return {};
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return to_c(mk->pos);
    } catch (...) {
        return {};
    }
}

int lh_list_marker_index(const lh_list_marker_t* m)
{
    try {
        if (!m) return 0;
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return mk->index;
    } catch (...) {
        return 0;
    }
}

uintptr_t lh_list_marker_font(const lh_list_marker_t* m)
{
    try {
        if (!m) return 0;
        const auto* mk = reinterpret_cast<const litehtml::list_marker*>(m);
        return mk->font;
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Accessor functions -- background_layer
 * -------------------------------------------------------------------------- */

lh_position_t lh_background_layer_border_box(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return {};
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return to_c(bl->border_box);
    } catch (...) {
        return {};
    }
}

lh_border_radiuses_t lh_background_layer_border_radius(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return {};
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return to_c(bl->border_radius);
    } catch (...) {
        return {};
    }
}

lh_position_t lh_background_layer_clip_box(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return {};
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return to_c(bl->clip_box);
    } catch (...) {
        return {};
    }
}

lh_position_t lh_background_layer_origin_box(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return {};
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return to_c(bl->origin_box);
    } catch (...) {
        return {};
    }
}

int lh_background_layer_attachment(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return 0;
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return static_cast<int>(bl->attachment);
    } catch (...) {
        return 0;
    }
}

int lh_background_layer_repeat(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return 0;
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return static_cast<int>(bl->repeat);
    } catch (...) {
        return 0;
    }
}

int lh_background_layer_is_root(const lh_background_layer_t* layer)
{
    try {
        if (!layer) return 0;
        const auto* bl = reinterpret_cast<const litehtml::background_layer*>(layer);
        return bl->is_root ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Accessor functions -- linear_gradient
 * -------------------------------------------------------------------------- */

lh_point_t lh_linear_gradient_start(const lh_linear_gradient_t* g)
{
    try {
        if (!g) return {};
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        return to_c(lg->start);
    } catch (...) {
        return {};
    }
}

lh_point_t lh_linear_gradient_end(const lh_linear_gradient_t* g)
{
    try {
        if (!g) return {};
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        return to_c(lg->end);
    } catch (...) {
        return {};
    }
}

int lh_linear_gradient_color_points_count(const lh_linear_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        return static_cast<int>(lg->color_points.size());
    } catch (...) {
        return 0;
    }
}

float lh_linear_gradient_color_point_offset(const lh_linear_gradient_t* g,
                                             int idx)
{
    try {
        if (!g) return 0.0f;
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        if (idx < 0 || idx >= static_cast<int>(lg->color_points.size()))
            return 0.0f;
        return lg->color_points[idx].offset;
    } catch (...) {
        return 0.0f;
    }
}

lh_web_color_t lh_linear_gradient_color_point_color(
    const lh_linear_gradient_t* g, int idx)
{
    try {
        if (!g) return {};
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        if (idx < 0 || idx >= static_cast<int>(lg->color_points.size()))
        {
            lh_web_color_t zero = {};
            return zero;
        }
        return to_c(lg->color_points[idx].color);
    } catch (...) {
        return {};
    }
}

int lh_linear_gradient_color_space(const lh_linear_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        return static_cast<int>(lg->color_space);
    } catch (...) {
        return 0;
    }
}

int lh_linear_gradient_hue_interpolation(const lh_linear_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* lg = reinterpret_cast<
            const litehtml::background_layer::linear_gradient*>(g);
        return static_cast<int>(lg->hue_interpolation);
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Accessor functions -- radial_gradient
 * -------------------------------------------------------------------------- */

lh_point_t lh_radial_gradient_position(const lh_radial_gradient_t* g)
{
    try {
        if (!g) return {};
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        return to_c(rg->position);
    } catch (...) {
        return {};
    }
}

lh_point_t lh_radial_gradient_radius(const lh_radial_gradient_t* g)
{
    try {
        if (!g) return {};
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        return to_c(rg->radius);
    } catch (...) {
        return {};
    }
}

int lh_radial_gradient_color_points_count(const lh_radial_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        return static_cast<int>(rg->color_points.size());
    } catch (...) {
        return 0;
    }
}

float lh_radial_gradient_color_point_offset(const lh_radial_gradient_t* g,
                                             int idx)
{
    try {
        if (!g) return 0.0f;
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        if (idx < 0 || idx >= static_cast<int>(rg->color_points.size()))
            return 0.0f;
        return rg->color_points[idx].offset;
    } catch (...) {
        return 0.0f;
    }
}

lh_web_color_t lh_radial_gradient_color_point_color(
    const lh_radial_gradient_t* g, int idx)
{
    try {
        if (!g) return {};
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        if (idx < 0 || idx >= static_cast<int>(rg->color_points.size()))
        {
            lh_web_color_t zero = {};
            return zero;
        }
        return to_c(rg->color_points[idx].color);
    } catch (...) {
        return {};
    }
}

int lh_radial_gradient_color_space(const lh_radial_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        return static_cast<int>(rg->color_space);
    } catch (...) {
        return 0;
    }
}

int lh_radial_gradient_hue_interpolation(const lh_radial_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* rg = reinterpret_cast<
            const litehtml::background_layer::radial_gradient*>(g);
        return static_cast<int>(rg->hue_interpolation);
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Accessor functions -- conic_gradient
 * -------------------------------------------------------------------------- */

lh_point_t lh_conic_gradient_position(const lh_conic_gradient_t* g)
{
    try {
        if (!g) return {};
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        return to_c(cg->position);
    } catch (...) {
        return {};
    }
}

float lh_conic_gradient_angle(const lh_conic_gradient_t* g)
{
    try {
        if (!g) return 0.0f;
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        return cg->angle;
    } catch (...) {
        return 0.0f;
    }
}

float lh_conic_gradient_radius(const lh_conic_gradient_t* g)
{
    try {
        if (!g) return 0.0f;
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        return cg->radius;
    } catch (...) {
        return 0.0f;
    }
}

int lh_conic_gradient_color_points_count(const lh_conic_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        return static_cast<int>(cg->color_points.size());
    } catch (...) {
        return 0;
    }
}

float lh_conic_gradient_color_point_offset(const lh_conic_gradient_t* g,
                                            int idx)
{
    try {
        if (!g) return 0.0f;
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        if (idx < 0 || idx >= static_cast<int>(cg->color_points.size()))
            return 0.0f;
        return cg->color_points[idx].offset;
    } catch (...) {
        return 0.0f;
    }
}

lh_web_color_t lh_conic_gradient_color_point_color(
    const lh_conic_gradient_t* g, int idx)
{
    try {
        if (!g) return {};
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        if (idx < 0 || idx >= static_cast<int>(cg->color_points.size()))
        {
            lh_web_color_t zero = {};
            return zero;
        }
        return to_c(cg->color_points[idx].color);
    } catch (...) {
        return {};
    }
}

int lh_conic_gradient_color_space(const lh_conic_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        return static_cast<int>(cg->color_space);
    } catch (...) {
        return 0;
    }
}

int lh_conic_gradient_hue_interpolation(const lh_conic_gradient_t* g)
{
    try {
        if (!g) return 0;
        const auto* cg = reinterpret_cast<
            const litehtml::background_layer::conic_gradient*>(g);
        return static_cast<int>(cg->hue_interpolation);
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Document lifecycle
 * -------------------------------------------------------------------------- */

lh_document_t* lh_document_create_from_string(
    const char* html,
    lh_container_vtable_t* vtable,
    void* user_data,
    const char* master_css,
    const char* user_styles)
{
    try {
        if (!html || !vtable) return nullptr;

        // Declared before the document, whose destructor calls into the container.
        auto container = std::make_unique<CDocumentContainer>(vtable, user_data);

        // litehtml's built-in master.css omits the HTML spec's `table` text-align
        // reset, so `<td align>` (mapped to an inherited text-align) leaks into
        // nested tables. Append it so default rendering matches browsers.
        // litehtml has no `start`; `left` is its LTR equivalent.
        std::string master = master_css
            ? master_css
            : (std::string(litehtml::master_css) + "\ntable { text-align: left; }\n");
        std::string user   = user_styles ? user_styles : "";

        litehtml::document::ptr doc = litehtml::document::createFromString(
            litehtml::estring(html, litehtml::encoding::utf_8,
                              litehtml::confidence::certain),
            container.get(), master, user);

        if (!doc) return nullptr;

        auto* internal    = new lh_document_internal;
        internal->doc       = doc;
        internal->container = container.release();

        return reinterpret_cast<lh_document_t*>(internal);
    } catch (...) {
        return nullptr;
    }
}

void lh_document_destroy(lh_document_t* doc)
{
    try {
        if (!doc) return;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        /* Drop the document (shared_ptr) first -- its destructor calls back into
           the container (e.g. delete_font), so the container must still be alive. */
        auto* container = internal->container;
        delete internal;
        delete container;
    } catch (...) {
    }
}

float lh_document_render(lh_document_t* doc, float max_width)
{
    try {
        if (!doc) return 0;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        return internal->doc->render(max_width);
    } catch (...) {
        return 0;
    }
}

void lh_document_draw(lh_document_t* doc,
                       uintptr_t hdc,
                       float x, float y,
                       const lh_position_t* clip)
{
    try {
        if (!doc) return;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);

        if (clip) {
            litehtml::position cpp_clip = to_cpp(*clip);
            internal->doc->draw(hdc, x, y, &cpp_clip);
        } else {
            internal->doc->draw(hdc, x, y, nullptr);
        }
    } catch (...) {
    }
}

float lh_document_width(const lh_document_t* doc)
{
    try {
        if (!doc) return 0;
        const auto* internal =
            reinterpret_cast<const lh_document_internal*>(doc);
        return internal->doc->width();
    } catch (...) {
        return 0;
    }
}

float lh_document_height(const lh_document_t* doc)
{
    try {
        if (!doc) return 0;
        const auto* internal =
            reinterpret_cast<const lh_document_internal*>(doc);
        return internal->doc->height();
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Document content manipulation
 * -------------------------------------------------------------------------- */

void lh_document_add_stylesheet(lh_document_t* doc,
                                const char* css_text,
                                const char* baseurl,
                                const char* media)
{
    try {
        if (!doc || !css_text || !css_text[0]) return;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);

        litehtml::css stylesheet;
        litehtml::media_query_list_list::ptr mq;
        if (media && media[0]) {
            auto mq_list = litehtml::parse_media_query_list(media, internal->doc);
            mq = std::make_shared<litehtml::media_query_list_list>();
            mq->add(mq_list);
        }
        // The engine only instantiates this template for strings and token vectors.
        stylesheet.parse_css_stylesheet(
            std::string(css_text),
            baseurl ? baseurl : "",
            internal->doc,
            mq);
        stylesheet.sort_selectors();

        litehtml::media_features features;
        internal->container->get_media_features(features);
        // Selectors of one @media block share a list; evaluating it per selector is quadratic.
        std::unordered_set<litehtml::media_query_list_list*> evaluated;
        auto evaluate = [&](const litehtml::media_query_list_list::ptr& list) {
            if (list && evaluated.insert(list.get()).second)
                list->apply_media_features(features);
        };
        evaluate(mq);
        for (const auto& selector : stylesheet.selectors())
            evaluate(selector->m_media_query);

        auto root = internal->doc->root();
        if (root) {
            root->apply_stylesheet(stylesheet);
            root->compute_styles();
        }
    } catch (...) {
    }
}

lh_element_t* lh_document_root(lh_document_t* doc)
{
    try {
        if (!doc) return nullptr;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto root = internal->doc->root();
        return reinterpret_cast<lh_element_t*>(root.get());
    } catch (...) {
        return nullptr;
    }
}

void lh_document_append_children_from_string(lh_document_t* doc,
                                              lh_element_t* parent,
                                              const char* html,
                                              int replace_existing)
{
    try {
        if (!doc || !parent || !html) return;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto* elem = reinterpret_cast<litehtml::element*>(parent);
        internal->doc->append_children_from_string(*elem, html, replace_existing != 0);
    } catch (...) {
    }
}

/* --------------------------------------------------------------------------
 * Mouse / interaction
 * -------------------------------------------------------------------------- */

int lh_document_on_mouse_over(lh_document_t* doc,
                               float x, float y,
                               float client_x, float client_y)
{
    try {
        if (!doc) return 0;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto& redraw_boxes = internal->redraw_boxes;
        redraw_boxes.clear();
        bool changed = internal->doc->on_mouse_over(x, y, client_x, client_y,
                                                     redraw_boxes);
        return changed ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

int lh_document_on_lbutton_down(lh_document_t* doc,
                                 float x, float y,
                                 float client_x, float client_y)
{
    try {
        if (!doc) return 0;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto& redraw_boxes = internal->redraw_boxes;
        redraw_boxes.clear();
        bool changed = internal->doc->on_lbutton_down(x, y, client_x, client_y,
                                                       redraw_boxes);
        return changed ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

int lh_document_on_lbutton_up(lh_document_t* doc,
                               float x, float y,
                               float client_x, float client_y)
{
    try {
        if (!doc) return 0;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto& redraw_boxes = internal->redraw_boxes;
        redraw_boxes.clear();
        bool changed = internal->doc->on_lbutton_up(x, y, client_x, client_y,
                                                     redraw_boxes);
        return changed ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

int lh_document_on_mouse_leave(lh_document_t* doc)
{
    try {
        if (!doc) return 0;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto& redraw_boxes = internal->redraw_boxes;
        redraw_boxes.clear();
        bool changed = internal->doc->on_mouse_leave(redraw_boxes);
        return changed ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

void lh_document_on_scroll(lh_document_t* doc,
                           float dx, float dy,
                           float x, float y,
                           float client_x, float client_y,
                           lh_point_t* moved)
{
    if (moved) *moved = {0, 0};
    try {
        if (!doc) return;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        internal->redraw_boxes.clear();
        if (!internal->doc->root_render()) return;
        // NaN would stay in the offset.
        if (!std::isfinite(dx)) dx = 0;
        if (!std::isfinite(dy)) dy = 0;
        for (const auto& scrolled : internal->doc->on_scroll(dx, dy, x, y, client_x, client_y)) {
            internal->redraw_boxes.push_back(scrolled.scroll_box);
            if (!moved) continue;
            moved->x += scrolled.dx;
            moved->y += scrolled.dy;
        }
    } catch (...) {
    }
}

void lh_document_get_redraw_boxes(const lh_document_t* doc,
                                  lh_inline_box_callback cb, void* ctx)
{
    try {
        if (!doc || !cb) return;
        const auto* internal = reinterpret_cast<const lh_document_internal*>(doc);
        for (const auto& box : internal->redraw_boxes) {
            lh_position_t pos = to_c(box);
            cb(&pos, ctx);
        }
    } catch (...) {
    }
}

int lh_document_media_changed(lh_document_t* doc)
{
    try {
        if (!doc) return 0;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        return internal->doc->media_changed() ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

/* --------------------------------------------------------------------------
 * Element introspection
 * -------------------------------------------------------------------------- */

lh_element_t* lh_element_parent(lh_element_t* el)
{
    try {
        if (!el) return nullptr;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        auto parent = elem->parent();
        if (!parent) return nullptr;
        return reinterpret_cast<lh_element_t*>(parent.get());
    } catch (...) {
        return nullptr;
    }
}

int lh_element_children_count(lh_element_t* el)
{
    try {
        if (!el) return 0;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return static_cast<int>(elem->children().size());
    } catch (...) {
        return 0;
    }
}

lh_element_t* lh_element_child_at(lh_element_t* el, int index)
{
    try {
        if (!el) return nullptr;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        const auto& kids = elem->children();
        if (index < 0 || index >= static_cast<int>(kids.size()))
            return nullptr;
        auto it = kids.begin();
        std::advance(it, index);
        return reinterpret_cast<lh_element_t*>(it->get());
    } catch (...) {
        return nullptr;
    }
}

int lh_element_is_text(lh_element_t* el)
{
    try {
        if (!el) return 0;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return elem->is_text() ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

uintptr_t lh_element_get_font(lh_element_t* el)
{
    try {
        if (!el) return 0;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return elem->css().get_font();
    } catch (...) {
        return 0;
    }
}

float lh_element_get_font_size(lh_element_t* el)
{
    try {
        if (!el) return 0.0f;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return elem->css().get_font_size();
    } catch (...) {
        return 0.0f;
    }
}

lh_element_t* lh_element_select_one(lh_element_t* el, const char* selector)
{
    try {
        if (!el || !selector) return nullptr;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        auto found = elem->select_one(selector);
        if (!found) return nullptr;
        return reinterpret_cast<lh_element_t*>(found.get());
    } catch (...) {
        return nullptr;
    }
}

void lh_element_get_placement(lh_element_t* el, lh_position_t* pos)
{
    try {
        if (!el || !pos) return;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        litehtml::position p = elem->get_placement();
        *pos = to_c(p);
    } catch (...) {
    }
}

int lh_element_get_clip(lh_element_t* el, lh_position_t* pos)
{
    try {
        if (!el || !pos) return 0;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        auto item_of = [](litehtml::element& e) {
            std::shared_ptr<litehtml::render_item> item;
            e.run_on_renderers([&item](const std::shared_ptr<litehtml::render_item>& ri) {
                item = ri;
                return false;
            });
            return item;
        };
        bool clips = false;
        litehtml::position clip;

        const auto display = elem->css().get_display();
        const bool own = display == litehtml::display_block || display == litehtml::display_inline_block ||
                         display == litehtml::display_flex || display == litehtml::display_inline_flex ||
                         display == litehtml::display_list_item || display == litehtml::display_table_cell ||
                         display == litehtml::display_table_caption;
        if (own && elem->css().get_overflow() > litehtml::overflow_visible) {
            if (auto item = item_of(*elem)) {
                clip = item->get_placement();
                clips = true;
            }
        }

        auto table = elem->parent();
        if (table && display != litehtml::display_table_caption &&
            (table->css().get_display() == litehtml::display_table ||
             table->css().get_display() == litehtml::display_inline_table) &&
            table->css().get_overflow() == litehtml::overflow_hidden &&
            table->css().get_border_collapse() == litehtml::border_collapse_separate) {
            if (auto item = item_of(*table)) {
                litehtml::position rows = item->get_placement();
                rows.y += item->get_draw_vertical_offset();
                rows.height -= item->get_draw_vertical_offset();
                for (const auto& child : item->children()) {
                    if (child->css().get_display() == litehtml::display_table_caption &&
                        child->css().get_caption_side() == litehtml::caption_side_bottom) {
                        rows.height -= child->height();
                    }
                }
                rows += item->get_paddings();
                clip = clips ? clip.intersect(rows) : rows;
                clips = true;
            }
        }
        if (clips) *pos = to_c(clip);
        return clips ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

void lh_element_get_text(lh_element_t* el,
                         void (*cb)(void* ctx, const char* text),
                         void* ctx)
{
    try {
        if (!el || !cb) return;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        litehtml::string text;
        elem->get_text(text);
        cb(ctx, text.c_str());
    } catch (...) {
    }
}

lh_element_owner_t* lh_element_ref(lh_element_t* el)
{
    try {
        if (!el) return nullptr;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return reinterpret_cast<lh_element_owner_t*>(
            new litehtml::element::ptr(elem->shared_from_this()));
    } catch (...) {
        return nullptr;
    }
}

void lh_element_unref(lh_element_owner_t* owner)
{
    try {
        delete reinterpret_cast<litehtml::element::ptr*>(owner);
    } catch (...) {
    }
}

int lh_element_walk_text(lh_element_t* first,
                         lh_element_t* last,
                         lh_element_callback cb,
                         void* ctx)
{
    try {
        if (!first || !last || !cb) return 0;
        auto* el  = reinterpret_cast<litehtml::element*>(first);
        auto* end = reinterpret_cast<litehtml::element*>(last);

        // Siblings left to visit on every level, outermost first
        using sibling = litehtml::elements_list::const_iterator;
        std::vector<std::pair<sibling, sibling>> levels;
        auto* top = el;
        while (auto parent = top->parent()) {
            const auto& kids = parent->children();
            auto it = std::find_if(kids.begin(), kids.end(),
                [top](const litehtml::element::ptr& kid) { return kid.get() == top; });
            // A replaced ::before still points at its old parent.
            if (it == kids.end()) return 0;
            levels.emplace_back(std::next(it), kids.end());
            top = parent.get();
        }
        auto doc = top->get_document();
        if (!doc || doc->root().get() != top) return 0;
        std::reverse(levels.begin(), levels.end());

        for (;;) {
            if (el->is_text()) cb(ctx, reinterpret_cast<lh_element_t*>(el));
            if (el == end) return 1;
            levels.emplace_back(el->children().begin(), el->children().end());
            while (levels.back().first == levels.back().second) {
                levels.pop_back();
                if (levels.empty()) return 0;
            }
            el = (levels.back().first++)->get();
        }
    } catch (...) {
        return 0;
    }
}

lh_element_t* lh_document_get_element_by_point(lh_document_t* doc,
                                                float x, float y,
                                                float client_x, float client_y)
{
    try {
        if (!doc) return nullptr;
        auto* internal = reinterpret_cast<lh_document_internal*>(doc);
        auto root_render = internal->doc->root_render();
        if (!root_render) return nullptr;
        auto el = root_render->get_element_by_point(x, y, client_x, client_y,
            [](const std::shared_ptr<litehtml::render_item>&) { return true; });
        if (!el) return nullptr;
        return reinterpret_cast<lh_element_t*>(el.get());
    } catch (...) {
        return nullptr;
    }
}

/* --------------------------------------------------------------------------
 * Inline box helpers
 *
 * get_inline_boxes() returns local-coordinate boxes from the render item.
 * We compute the same parent-chain offset that get_placement() uses, then
 * apply it to each box so callers get absolute document coordinates.
 * -------------------------------------------------------------------------- */

/* Compute parent-chain offset: placement.{x,y} - m_pos.{x,y} */
static void compute_ri_offset(const std::shared_ptr<litehtml::render_item>& ri,
                               float& ox, float& oy)
{
    litehtml::position placement = ri->get_placement();
    litehtml::position pos = ri->pos();
    ox = placement.x - pos.x;
    oy = placement.y - pos.y;
}

int lh_element_get_inline_boxes_count(lh_element_t* el)
{
    try {
        if (!el) return 0;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        auto ri = elem->get_render_item();
        if (!ri) return 0;
        litehtml::position::vector boxes;
        ri->get_inline_boxes(boxes);
        return static_cast<int>(boxes.size());
    } catch (...) {
        return 0;
    }
}

void lh_element_get_inline_box_at(lh_element_t* el, int index, lh_position_t* pos)
{
    try {
        if (!el || !pos) return;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        auto ri = elem->get_render_item();
        if (!ri) return;

        litehtml::position::vector boxes;
        ri->get_inline_boxes(boxes);
        if (index < 0 || index >= static_cast<int>(boxes.size()))
            return;

        float ox, oy;
        compute_ri_offset(ri, ox, oy);

        litehtml::position box = boxes[index];
        box.x += ox;
        box.y += oy;
        *pos = to_c(box);
    } catch (...) {
    }
}

void lh_element_get_inline_boxes(lh_element_t* el, lh_inline_box_callback cb, void* ctx)
{
    try {
        if (!el || !cb) return;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        auto ri = elem->get_render_item();
        if (!ri) return;

        litehtml::position::vector boxes;
        ri->get_inline_boxes(boxes);
        if (boxes.empty()) return;

        float ox, oy;
        compute_ri_offset(ri, ox, oy);

        for (const auto& box_ : boxes)
        {
            litehtml::position abs = box_;
            abs.x += ox;
            abs.y += oy;
            lh_position_t pos = to_c(abs);
            cb(&pos, ctx);
        }
    } catch (...) {
    }
}

int lh_element_get_text_align(lh_element_t* el)
{
    try {
        if (!el) return 0;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return static_cast<int>(elem->css().get_text_align());
    } catch (...) {
        return 0;
    }
}

float lh_element_get_line_height(lh_element_t* el)
{
    try {
        if (!el) return 0.0f;
        auto* elem = reinterpret_cast<litehtml::element*>(el);
        return elem->css().line_height().computed_value;
    } catch (...) {
        return 0.0f;
    }
}

} /* extern "C" */
